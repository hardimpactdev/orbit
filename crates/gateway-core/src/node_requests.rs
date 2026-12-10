//! Core NATS requests from nodes. The subscription pattern identifies the caller and
//! the only reply capability given to the handler is bound to that caller's inbox.

use std::future::{Future, ready};

use async_nats::{Client, HeaderMap, Message, Subject, Subscriber};
use axum::body::Bytes;
use futures::{Stream, StreamExt};
use orbit_proto::subject;

/// A request admitted on the authenticated node\'s subject.
pub struct NodeRequest {
    pub node: String,
    pub payload: Bytes,
    pub headers: Option<HeaderMap>,
    pub reply: NodeReply,
}

/// A single response to the validated inbox. Only this module can choose its destination.
pub struct NodeReply {
    client: Client,
    inbox: Subject,
}

impl NodeReply {
    pub async fn bytes(self, payload: Bytes) -> anyhow::Result<()> {
        Ok(self.client.publish(self.inbox, payload).await?)
    }

    pub async fn json(self, value: &impl serde::Serialize) -> anyhow::Result<()> {
        self.bytes(serde_json::to_vec(value)?.into()).await
    }

    pub async fn with_headers(self, headers: HeaderMap, payload: Bytes) -> anyhow::Result<()> {
        Ok(self
            .client
            .publish_with_headers(self.inbox, headers, payload)
            .await?)
    }
}

/// A subscription to a node endpoint. Its single wildcard is the node identity
/// scoped by NATS publish permissions. Use the same pattern to subscribe and parse.
pub struct NodeRequests<S = Subscriber> {
    client: Client,
    pattern: String,
    messages: S,
}

impl NodeRequests {
    pub async fn subscribe(client: &Client, pattern: String) -> anyhow::Result<Self> {
        anyhow::ensure!(
            pattern
                .split_once(".agent.*.")
                .is_some_and(|(prefix, endpoint)| orbit_proto::is_subject_token(prefix)
                    && orbit_proto::is_subject_token(endpoint)),
            "expected a <prefix>.agent.*.<endpoint> subscription"
        );
        let messages = client.subscribe(pattern.clone()).await?;
        Ok(Self {
            client: client.clone(),
            pattern,
            messages,
        })
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn fixture<I: IntoIterator<Item = Message>>(
        client: &Client,
        pattern: String,
        messages: I,
    ) -> NodeRequests<futures::stream::Iter<I::IntoIter>> {
        NodeRequests {
            client: client.clone(),
            pattern,
            messages: futures::stream::iter(messages),
        }
    }

    pub async fn unsubscribe(&mut self) -> Result<(), async_nats::UnsubscribeError> {
        self.messages.unsubscribe().await
    }
}

impl<S: Stream<Item = Message> + Unpin> NodeRequests<S> {
    /// Lets a responder select between validated subscriptions during shutdown.
    pub async fn next(&mut self) -> Option<NodeRequest> {
        self.requests().next().await
    }

    fn requests(&mut self) -> impl Stream<Item = NodeRequest> + Unpin + '_ {
        let pattern = &self.pattern;
        let client = &self.client;
        self.messages
            .by_ref()
            .filter_map(move |message| ready(checked(client, pattern, message)))
    }

    /// One slot serves requests in order. More slots bound concurrent handlers.
    pub async fn serve<F, E>(&mut self, concurrency: usize, handler: impl Fn(NodeRequest) -> F)
    where
        F: Future<Output = Result<(), E>>,
        E: std::fmt::Display,
    {
        let endpoint = self.pattern.clone();
        let endpoint = endpoint.as_str();
        self.requests()
            .for_each_concurrent(concurrency.max(1), |request| {
                let result = handler(request);
                async move {
                    if let Err(error) = result.await {
                        tracing::warn!(endpoint, %error, "answer a node request");
                    }
                }
            })
            .await;
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
pub fn test_message(subject: String, reply: Option<&str>, payload: Vec<u8>) -> Message {
    Message {
        subject: subject.into(),
        reply: reply.map(|s| s.to_owned().into()),
        payload: payload.into(),
        headers: None,
        status: None,
        description: None,
        length: 0,
    }
}

fn checked(client: &Client, pattern: &str, msg: Message) -> Option<NodeRequest> {
    let (prefix, suffix) = pattern.split_once('*')?;
    let node = msg.subject.strip_prefix(prefix)?.strip_suffix(suffix)?;
    let Some(inbox) = msg.reply.filter(|inbox| subject::own_inbox(node, inbox)) else {
        tracing::warn!(
            node,
            endpoint = pattern,
            "dropping node request without an owned reply inbox"
        );
        return None;
    };
    Some(NodeRequest {
        node: node.to_owned(),
        payload: msg.payload,
        headers: msg.headers,
        reply: NodeReply {
            client: client.clone(),
            inbox,
        },
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn invalid_requests() -> Vec<Message> {
        let topic = subject::power("orbit", "node");
        let mut messages: Vec<_> = [
            None,
            Some("$JS.API.STREAM.DELETE.ORBIT_ORDERS"),
            Some("$KV.orbit_presence.victim"),
            Some("_INBOX.other.abc"),
            Some("_INBOX.node.*"),
        ]
        .into_iter()
        .map(|reply| test_message(topic.clone(), reply, vec![]))
        .collect();
        // An owned reply cannot rescue a malformed node or a different endpoint.
        for topic in [
            "orbit.agent.a.b.power",
            "orbit.agent.node.managed",
            "other.agent.node.power",
        ] {
            messages.push(test_message(
                topic.to_owned(),
                Some("_INBOX.node.abc"),
                vec![],
            ));
        }
        messages
    }

    #[tokio::test]
    async fn subscriptions_require_the_wildcard_to_identify_the_node() {
        let state = crate::AppState::offline().await;
        for pattern in ["*.agent.node.power", "orbit.agent.*.*", "orbit.agent.*.>"] {
            assert!(
                NodeRequests::subscribe(&state.nats, pattern.to_owned())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn invalid_requests_never_reach_the_reply_handler() {
        let state = crate::AppState::offline().await;
        let mut requests =
            NodeRequests::fixture(&state.nats, subject::power_all("orbit"), invalid_requests());
        let calls = Cell::new(0);
        requests
            .serve(32, |request| {
                calls.set(calls.get() + 1);
                request.reply.bytes(Bytes::new())
            })
            .await;
        assert_eq!(calls.get(), 0);
    }

    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_only_the_owned_reply_is_published() {
        use std::sync::atomic::Ordering;
        let server = crate::bus::test_nats::Nats::start().await;
        let client = server.connect().await;
        let inbox = "_INBOX.node.mux.abc";
        let mut replies = client.subscribe(inbox).await.unwrap();
        client.flush().await.unwrap();

        let mut messages = invalid_requests();
        messages.push(test_message(
            subject::power("orbit", "node"),
            Some(inbox),
            b"ok".to_vec(),
        ));
        let mut requests = NodeRequests::fixture(&client, subject::power_all("orbit"), messages);
        requests
            .serve(1, |request| request.reply.bytes(request.payload))
            .await;
        client.flush().await.unwrap();
        assert_eq!(client.statistics().out_messages.load(Ordering::Relaxed), 1);
        let reply = tokio::time::timeout(std::time::Duration::from_secs(2), replies.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.payload.as_ref(), b"ok");
    }
}
