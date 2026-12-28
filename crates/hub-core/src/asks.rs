//! What the nodes tell and ask the Hub ([`orbit_proto::ask`]) over the message bus, beside the NATS subscriptions
//! ([`crate::node_requests`]) while the fleet moves from one to the other.
//!
//! Each part of the Hub names what it answers with [`Asks::on`], and decides the answer in the same place as for NATS. One
//! service answers them all. The Hub makes it once for each client of the bus ([`Asks::serve`]), and that client opens it
//! again on every new connection, so a connection never adds another one. What nobody answers yet is refused as
//! [`NOT_READY`], and the node asks again.
//!
//! A request counts only from the node its subject names, with the credentials that the records have for that node now.
//!
//! A node that is on both transports for a while can tell the same thing over each. [`Copies`] knows the second one.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use axum::body::Bytes;
use futures::future::BoxFuture;
use laravel::context::Context;
use orbit_bus_client::client::{Request, Serving};
use orbit_bus_client::{Client, Error};
pub use orbit_bus_proto::Refusal;
use orbit_bus_proto::directory::Generation;
use orbit_bus_proto::{Principal, fleet};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};

use crate::db;
use crate::presence::Transport;

/// The Hub does not answer this yet. The node asks again.
pub const NOT_READY: &str = "hub.not_ready";
/// The request is not what its name says.
pub const INVALID: &str = "hub.request_invalid";
/// The Hub could not answer. Its log says why.
pub const FAILED: &str = "hub.failed";
/// The node is not one the Hub records, or asked with credentials that ended.
pub const UNKNOWN_NODE: &str = "hub.node_unknown";
/// What the node asks for is not for it.
pub const DENIED: &str = "hub.request_denied";

type Handler = dyn Fn(String, Bytes) -> BoxFuture<'static, Result<Bytes, Refusal>> + Send + Sync;

/// Who answers what.
#[derive(Clone, Default)]
pub struct Asks(Arc<RwLock<HashMap<&'static str, Arc<Handler>>>>);

impl std::fmt::Debug for Asks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.names()).finish()
    }
}

/// Reads a request. The refusal never quotes it: it may hold a secret.
///
/// # Errors
/// [`INVALID`].
pub fn read<T: DeserializeOwned>(payload: &[u8]) -> Result<T, Refusal> {
    serde_json::from_slice(payload).map_err(|_| Refusal::new(INVALID, "the request is malformed"))
}

fn json(answer: &impl Serialize) -> Result<Bytes, Failure> {
    let answer = serde_json::to_vec(answer).map_err(|error| Failure::Failed(error.to_string()))?;
    Ok(answer.into())
}

impl Asks {
    /// Answers `what` from now on with the JSON of what `handler` makes of the node and what it sent. It takes the place of
    /// the handler before it.
    pub fn on<F, T, E>(
        &self,
        what: &'static str,
        handler: impl Fn(String, Bytes) -> F + Send + Sync + 'static,
    ) where
        F: Future<Output = Result<T, E>> + Send + 'static,
        T: Serialize,
        E: Into<Failure>,
    {
        self.on_bytes(what, move |node, payload| {
            let answer = handler(node, payload);
            async move { json(&answer.await.map_err(Into::into)?) }
        });
    }

    /// [`Self::on`], for an answer that is no JSON. A handler's error goes to the Hub's log, and the node learns only
    /// [`FAILED`].
    pub fn on_bytes<F, E>(
        &self,
        what: &'static str,
        handler: impl Fn(String, Bytes) -> F + Send + Sync + 'static,
    ) where
        F: Future<Output = Result<Bytes, E>> + Send + 'static,
        E: Into<Failure>,
    {
        let handler: Arc<Handler> = Arc::new(move |node: String, payload| {
            let answer = handler(node.clone(), payload);
            Box::pin(async move {
                answer.await.map_err(|error| match error.into() {
                    Failure::Refused(refusal) => refusal,
                    Failure::Failed(why) => {
                        tracing::warn!(%node, what, error = %why, "a node's request failed");
                        Refusal::new(FAILED, "the Hub could not answer")
                    }
                })
            })
        });
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(what, handler);
    }

    /// What is answered now, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        let handlers = self.0.read().unwrap_or_else(PoisonError::into_inner);
        let mut names: Vec<_> = handlers.keys().copied().collect();
        names.sort_unstable();
        names
    }

    /// The answer to one request on `subject` from `from` with its credentials of `generation`.
    ///
    /// # Errors
    /// A refusal, which the node gets.
    pub async fn answer(
        &self,
        subject: &str,
        from: &Principal,
        generation: &Generation,
        payload: Bytes,
    ) -> Result<Bytes, Refusal> {
        let invalid = || Refusal::new(INVALID, "no node asks this");
        let node = fleet::node_of(subject).ok_or_else(invalid)?;
        // The bus let the node use only its own subject.
        if *from != Principal::Node(node.to_owned()) {
            return Err(invalid());
        }
        let what = subject
            .strip_prefix("hub.")
            .and_then(|rest| rest.split('.').next())
            .ok_or_else(invalid)?;
        // A new key may have ended the credentials since the bus let the request through.
        match db::bus_access::holds(node, generation).await {
            Ok(true) => {}
            Ok(false) => {
                let why = "the Hub does not know the node by these credentials";
                return Err(Refusal::new(UNKNOWN_NODE, why));
            }
            Err(error) => {
                tracing::warn!(%node, what, %error, "cannot tell whose request it is");
                return Err(Refusal::new(FAILED, "the Hub could not answer"));
            }
        }
        let handler = self
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(what)
            .cloned();
        match handler {
            Some(handler) => handler(node.to_owned(), payload).await,
            None => Err(Refusal::new(NOT_READY, "the Hub does not answer this yet")),
        }
    }

    /// Serves every node over `bus` until the answer is dropped, also on the connections that `bus` makes later. Call it once
    /// for a client.
    ///
    /// # Errors
    /// The bus refused it, or there is no application to answer within.
    pub async fn serve(&self, bus: &Client) -> Result<Serving, Error> {
        let context = Context::current()
            .ok_or_else(|| Error::Lost("there is no application to answer the nodes".into()))?;
        let asks = self.clone();
        bus.serve_calls("hub.*.*", move |request: Request| {
            let asks = asks.clone();
            context.clone().scope(async move {
                let (from, generation) = (&request.from, &request.generation);
                asks.answer(&request.subject, from, generation, request.payload)
                    .await
            })
        })
        .await
    }

    /// Tests: the answer to `node`, which asks with the key in the records.
    ///
    /// # Errors
    /// As [`Self::answer`].
    #[cfg(any(test, feature = "test-fixtures"))]
    pub async fn test_ask(
        &self,
        what: &str,
        node: &str,
        payload: impl Into<Bytes>,
    ) -> Result<Bytes, Refusal> {
        let record = db::get_node(node).await.expect("the records can be read");
        let key = record.and_then(|node| node.nats_key).unwrap_or_default();
        let generation = db::bus_access::node_generation(&key);
        let from = Principal::Node(node.to_owned());
        let subject = fleet::to_hub(what, node);
        self.answer(&subject, &from, &generation, payload.into())
            .await
    }
}

/// Why a handler has no answer.
#[derive(Debug)]
pub enum Failure {
    /// The node learns this.
    Refused(Refusal),
    /// Only the log does.
    Failed(String),
}

impl From<Refusal> for Failure {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<laravel::Error> for Failure {
    fn from(error: laravel::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<anyhow::Error> for Failure {
    /// A refusal stays one.
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<Refusal>() {
            Ok(refusal) => Self::Refused(refusal),
            Err(error) => Self::Failed(format!("{error:#}")),
        }
    }
}

/// How many reports [`Copies`] remembers. A copy comes within moments of the first.
const REMEMBERED: usize = 1024;

/// One report of one node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report([u8; 32]);

impl Report {
    /// `payload`, as `node` told it. The same report has the same content, whichever way it came.
    #[must_use]
    pub fn of(node: &str, payload: &impl Serialize) -> Self {
        let mut digest = Sha256::new_with_prefix((node.len() as u64).to_be_bytes());
        digest.update(node);
        digest.update(serde_json::to_vec(payload).unwrap_or_default());
        Self(digest.finalize().into())
    }
}

/// The reports the Hub took of late, and over which transport each came. NATS alone goes on as it always did: a report that
/// comes over NATS again is a copy only of one that came over the bus.
#[derive(Debug, Default)]
pub struct Copies(Mutex<VecDeque<(Report, Transport)>>);

impl Copies {
    fn taken(&self) -> std::sync::MutexGuard<'_, VecDeque<(Report, Transport)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `report` came over the other transport before.
    #[must_use]
    pub fn came_over_other(&self, report: &Report, via: Transport) -> bool {
        self.taken()
            .iter()
            .any(|(taken, before)| taken == report && *before != via)
    }

    /// Whether `report` came over `via` before.
    #[must_use]
    pub fn came_over(&self, report: &Report, via: Transport) -> bool {
        self.taken().contains(&(*report, via))
    }

    /// Notes that the Hub took `report`.
    pub fn take(&self, report: Report, via: Transport) {
        let mut taken = self.taken();
        if taken.contains(&(report, via)) {
            return;
        }
        if taken.len() == REMEMBERED {
            taken.pop_front();
        }
        taken.push_back((report, via));
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;

    async fn node(name: &str) -> Generation {
        let key = format!("key of {name}");
        db::insert_node(name, name, &[], Utc::now()).await.unwrap();
        db::set_nats_key(name, &key).await.unwrap();
        db::bus_access::node_generation(&key)
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_is_answered_as_itself_and_learns_no_reason() {
        let generation = node("a").await;
        node("b").await;
        let asks = Asks::default();
        asks.on("echo", async |node, payload: Bytes| {
            Ok::<_, Failure>((node, read::<String>(&payload)?))
        });
        asks.on("broken", async |_, _| {
            Err::<(), _>(anyhow::anyhow!("the password synthetic-secret is wrong"))
        });
        let ask = async |subject: &str, from: &str, payload: &'static str| {
            let from = Principal::Node(from.into());
            let payload = Bytes::from_static(payload.as_bytes());
            let answer = asks.answer(subject, &from, &generation, payload);
            let answer = answer.await.map_err(|refusal| {
                assert!(!refusal.message.contains("synthetic-secret"), "{refusal}");
                refusal.code
            })?;
            Ok::<_, String>(String::from_utf8(answer.to_vec()).unwrap())
        };
        assert_eq!(
            ask("hub.echo.a", "a", r#""hi""#).await.unwrap(),
            r#"["a","hi"]"#
        );
        for (subject, from, payload, code) in [
            ("hub.echo.a", "b", r#""hi""#, INVALID),
            ("hub.echo.a", "a", "synthetic-secret", INVALID),
            ("hub.echo", "a", "", INVALID),
            ("node.a.order", "a", "", INVALID),
            // The credentials are those of a.
            ("hub.echo.b", "b", r#""hi""#, UNKNOWN_NODE),
            ("hub.echo.nobody", "nobody", r#""hi""#, UNKNOWN_NODE),
            ("hub.later.a", "a", "", NOT_READY),
            ("hub.broken.a", "a", "", FAILED),
        ] {
            let refused = ask(subject, from, payload).await.unwrap_err();
            assert_eq!(refused, code, "{subject}");
        }
    }

    /// The bus let the request through a moment before the node got another key, or none.
    #[laravel::test(app = crate::testing::testing)]
    async fn credentials_that_ended_ask_nothing() {
        let former = node("a").await;
        let asks = Asks::default();
        asks.on("echo", async |node: String, _| Ok::<_, Failure>(node));
        let from = Principal::Node("a".into());
        let ask = async |generation: &Generation| {
            let answer = asks.answer("hub.echo.a", &from, generation, Bytes::new());
            answer.await.map(drop).map_err(|refusal| refusal.code)
        };
        assert_eq!(ask(&former).await, Ok(()));
        db::set_nats_key("a", "another key").await.unwrap();
        assert_eq!(ask(&former).await, Err(UNKNOWN_NODE.into()));
        let current = db::bus_access::node_generation("another key");
        assert_eq!(ask(&current).await, Ok(()));
        db::revoke_unjoined_node("a").await.unwrap();
        assert_eq!(ask(&current).await, Err(UNKNOWN_NODE.into()));
    }

    #[test]
    fn a_copy_is_what_came_over_the_other_transport() {
        use Transport::{Bus, Nats};
        let copies = Copies::default();
        let report = Report::of("a", &"done");
        copies.take(report, Nats);
        assert!(copies.came_over_other(&report, Bus));
        assert!(!copies.came_over_other(&report, Nats), "NATS said it once");
        assert!(!copies.came_over(&report, Bus));
        for other in [Report::of("b", &"done"), Report::of("a", &"running")] {
            assert!(!copies.came_over_other(&other, Bus));
        }
        for n in 0..REMEMBERED {
            copies.take(Report::of("b", &n), Bus);
        }
        assert!(!copies.came_over_other(&report, Bus), "it is long ago");
        assert_eq!(copies.taken().len(), REMEMBERED);
    }
}
