//! What the nodes tell and ask the Hub ([`orbit_proto::ask`]) over the message bus, beside the NATS subscriptions
//! ([`crate::node_requests`]) while the fleet moves from one to the other.
//!
//! Each part of the Hub names what it answers with [`Asks::on`], and decides the answer in the same place as for NATS. One
//! service answers them all. The Hub makes it once for each client of the bus ([`Asks::serve`]), and that client opens it
//! again on every new connection, so a connection never adds another one. What nobody answers yet is refused as
//! [`NOT_READY`], and the node asks again.
//!
//! A request counts only from the node its subject names by its identity, with the credentials that the records have for that
//! node now. What answers it gets the node's name.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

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

use crate::db;
use crate::node_id::NodeId;

/// The Hub does not answer this yet. The node asks again.
pub const NOT_READY: &str = "hub.not_ready";
/// The request is not what its name says.
pub const INVALID: &str = orbit_proto::ask::INVALID;
/// The Hub could not answer. Its log says why.
pub const FAILED: &str = "hub.failed";
/// The node is not one the Hub records, or asked with credentials that ended.
pub const UNKNOWN_NODE: &str = "hub.node_unknown";
/// What the node asks for is not for it.
pub const DENIED: &str = orbit_proto::ask::DENIED;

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
        let unknown = || {
            let why = "the Hub does not know the node by these credentials";
            Refusal::new(UNKNOWN_NODE, why)
        };
        // Its identity, and nothing else.
        let id = node.parse::<NodeId>().map_err(|_| unknown())?;
        let what = subject
            .strip_prefix("hub.")
            .and_then(|rest| rest.split('.').next())
            .ok_or_else(invalid)?;
        // A new key may have ended the credentials since the bus let the request through.
        let node = match db::bus_access::holds(id, generation).await {
            Ok(Some(name)) => name,
            Ok(None) => return Err(unknown()),
            Err(error) => {
                tracing::warn!(%node, what, %error, "cannot tell whose request it is");
                return Err(Refusal::new(FAILED, "the Hub could not answer"));
            }
        };
        let handler = self
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(what)
            .cloned();
        match handler {
            Some(handler) => handler(node, payload).await,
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
        // A stranger asks as someone the records do not have.
        let id = record.as_ref().map_or_else(NodeId::new, |node| node.id);
        let id = id.to_string();
        let key = record.and_then(|node| node.nats_key).unwrap_or_default();
        let generation = db::bus_access::node_generation(&key);
        let from = Principal::Node(id.clone());
        let subject = fleet::to_hub(what, &id);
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
        let [a, b] = ["a", "b"].map(db::node_ids::require);
        let (a, b) = (a.await.unwrap(), b.await.unwrap());
        let on = |what: &str, node: &dyn std::fmt::Display| format!("hub.{what}.{node}");
        let asks = Asks::default();
        asks.on("echo", async |node, payload: Bytes| {
            Ok::<_, Failure>((node, read::<String>(&payload)?))
        });
        asks.on("broken", async |_, _| {
            Err::<(), _>(anyhow::anyhow!("the password synthetic-secret is wrong"))
        });
        let ask = async |subject: &str, from: &dyn std::fmt::Display, payload: &'static str| {
            let from = Principal::Node(from.to_string());
            let payload = Bytes::from_static(payload.as_bytes());
            let answer = asks.answer(subject, &from, &generation, payload);
            let answer = answer.await.map_err(|refusal| {
                assert!(!refusal.message.contains("synthetic-secret"), "{refusal}");
                refusal.code
            })?;
            Ok::<_, String>(String::from_utf8(answer.to_vec()).unwrap())
        };
        assert_eq!(
            ask(&on("echo", &a), &a, r#""hi""#).await.unwrap(),
            r#"["a","hi"]"#
        );
        let stranger = NodeId::new();
        for (subject, from, payload, code) in [
            (on("echo", &a), a.to_string(), "synthetic-secret", INVALID),
            (on("echo", &a), b.to_string(), r#""hi""#, INVALID),
            ("hub.echo".into(), a.to_string(), "", INVALID),
            (format!("node.{a}.order"), a.to_string(), "", INVALID),
            // The credentials are those of a.
            (on("echo", &b), b.to_string(), r#""hi""#, UNKNOWN_NODE),
            (
                on("echo", &stranger),
                stranger.to_string(),
                r#""hi""#,
                UNKNOWN_NODE,
            ),
            // Nobody is its name here, whatever it has on NATS.
            ("hub.echo.a".into(), "a".into(), r#""hi""#, UNKNOWN_NODE),
            (on("later", &a), a.to_string(), "", NOT_READY),
            (on("broken", &a), a.to_string(), "", FAILED),
        ] {
            let refused = ask(&subject, &from, payload).await.unwrap_err();
            assert_eq!(refused, code, "{subject}");
        }
    }

    /// The bus let the request through a moment before the node got another key, or none.
    #[laravel::test(app = crate::testing::testing)]
    async fn credentials_that_ended_ask_nothing() {
        let former = node("a").await;
        let asks = Asks::default();
        asks.on("echo", async |node: String, _| Ok::<_, Failure>(node));
        let id = db::node_ids::require("a").await.unwrap().to_string();
        let from = Principal::Node(id.clone());
        let ask = async |generation: &Generation| {
            let subject = fleet::to_hub("echo", &id);
            let answer = asks.answer(&subject, &from, generation, Bytes::new());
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
}
