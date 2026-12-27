//! What the Hub's nodes tell and ask it ([`orbit_proto::ask`]), over the message bus.
//!
//! One service answers them all. The Hub registers it before it gives the bus the list of who may connect
//! ([`crate::bus_access`]), so no node ever finds nobody there. Each part of the Hub names what it answers with
//! [`Asks::on`]. What nobody answers yet, such as while the Hub still recovers its Operations, is refused as
//! [`NOT_READY`], and the node asks again.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

use bytes::Bytes;
use futures::future::BoxFuture;
use laravel::context::Context;
use orbit_bus_client::client::Serving;
use orbit_bus_client::{Client, Error};
use orbit_bus_proto::directory::Generation;
use orbit_bus_proto::{Principal, Refusal, fleet};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// The Hub does not answer this yet. The node asks again.
pub const NOT_READY: &str = "hub.not_ready";
/// The request is not what its name says.
pub const INVALID: &str = "hub.request_invalid";
/// The Hub could not answer. Its log says why.
pub const FAILED: &str = "hub.failed";

type Handler =
    dyn Fn(String, Generation, Bytes) -> BoxFuture<'static, Result<Bytes, Refusal>> + Send + Sync;

/// Who answers what.
#[derive(Clone, Default)]
pub struct Asks(Arc<RwLock<HashMap<&'static str, Arc<Handler>>>>);

impl std::fmt::Debug for Asks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let handlers = self.0.read().unwrap_or_else(PoisonError::into_inner);
        f.debug_set().entries(handlers.keys()).finish()
    }
}

/// Reads a request. The refusal never quotes it: it may hold a secret.
///
/// # Errors
/// [`INVALID`].
pub fn read<T: DeserializeOwned>(payload: &[u8]) -> Result<T, Refusal> {
    serde_json::from_slice(payload).map_err(|_| Refusal::new(INVALID, "the request is malformed"))
}

impl Asks {
    /// Answers `what` from now on with `handler`, which gets the node and what it sent. Its error goes to the Hub's log, and
    /// the node learns only [`FAILED`].
    pub fn on<F, T, E>(
        &self,
        what: &'static str,
        handler: impl Fn(String, Bytes) -> F + Send + Sync + 'static,
    ) where
        F: Future<Output = Result<T, E>> + Send + 'static,
        T: Serialize,
        E: Into<Failure>,
    {
        self.on_credential(what, move |node, _, payload| handler(node, payload));
    }

    /// [`Self::on`], and `handler` also gets which of its credentials the node asked with. A new key may have ended them since
    /// the bus let the request through.
    pub fn on_credential<F, T, E>(
        &self,
        what: &'static str,
        handler: impl Fn(String, Generation, Bytes) -> F + Send + Sync + 'static,
    ) where
        F: Future<Output = Result<T, E>> + Send + 'static,
        T: Serialize,
        E: Into<Failure>,
    {
        let handler: Arc<Handler> = Arc::new(move |node: String, generation, payload| {
            let answer = handler(node.clone(), generation, payload);
            Box::pin(async move {
                let failed = |why: &dyn std::fmt::Display| {
                    tracing::warn!(%node, what, error = %why, "a node's request failed");
                    Refusal::new(FAILED, "the Hub could not answer")
                };
                match answer.await.map_err(Into::into) {
                    Ok(answer) => serde_json::to_vec(&answer)
                        .map(Bytes::from)
                        .map_err(|error| failed(&error)),
                    Err(Failure::Refused(refusal)) => Err(refusal),
                    Err(Failure::Failed(why)) => Err(failed(&why)),
                }
            })
        });
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(what, handler);
    }

    /// The answer to one request on `subject` from `from` with its credentials of `generation`.
    ///
    /// # Errors
    /// A refusal, which the node gets.
    pub async fn answer(
        &self,
        subject: &str,
        from: &Principal,
        generation: Generation,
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
        let handler = self
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(what)
            .cloned();
        match handler {
            Some(handler) => handler(node.to_owned(), generation, payload).await,
            None => Err(Refusal::new(NOT_READY, "the Hub does not answer this yet")),
        }
    }

    /// Serves every node over `bus` until the answer is dropped.
    ///
    /// # Errors
    /// The bus refused it, or there is no application to answer within.
    pub async fn serve(&self, bus: &Client) -> Result<Serving, Error> {
        let context = Context::current()
            .ok_or_else(|| Error::Lost("there is no application to answer the nodes".into()))?;
        let asks = self.clone();
        bus.serve_calls("hub.*.*", move |request| {
            let asks = asks.clone();
            context.clone().scope(async move {
                let (from, generation) = (&request.from, request.generation);
                asks.answer(&request.subject, from, generation, request.payload)
                    .await
            })
        })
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
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(format!("{error:#}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_node_is_answered_as_itself_and_learns_no_reason() {
        let asks = Asks::default();
        asks.on("echo", async |node, payload: Bytes| {
            Ok::<_, Failure>((node, read::<String>(&payload)?))
        });
        asks.on("broken", async |_, _| {
            Err::<(), _>(anyhow::anyhow!("the password hunter2 is wrong"))
        });
        let ask = async |subject: &str, from: &str, payload: &'static str| {
            let from = Principal::Node(from.into());
            let payload = Bytes::from_static(payload.as_bytes());
            let answer = asks.answer(subject, &from, Generation::default(), payload);
            let answer = answer.await.map_err(|refusal| {
                assert!(!refusal.message.contains("hunter2"), "{refusal}");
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
            ("hub.echo.a", "a", "hunter2", INVALID),
            ("hub.echo", "a", "", INVALID),
            ("node.a.order", "a", "", INVALID),
            ("hub.later.a", "a", "", NOT_READY),
            ("hub.broken.a", "a", "", FAILED),
        ] {
            assert_eq!(
                ask(subject, from, payload).await.unwrap_err(),
                code,
                "{subject}"
            );
        }
    }
}
