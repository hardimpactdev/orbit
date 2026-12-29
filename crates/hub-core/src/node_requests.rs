//! Core NATS requests from nodes. What they ask here they can ask over the message bus too ([`crate::asks`]). The subscription pattern identifies the caller and
//! the only reply capability given to the handler is bound to that caller's inbox, or to
//! the service reply `nats-server` made for a caller in another account.

use std::future::{Future, ready};

use async_nats::{Client, HeaderMap, Message, Subject, Subscriber};
use axum::body::Bytes;
use futures::{Stream, StreamExt};
use orbit_proto::firewall::confirm;
use orbit_proto::{ask, instance_inventory, subject};

/// A request admitted on the authenticated node\'s subject.
pub struct NodeRequest {
    pub node: String,
    pub payload: Bytes,
    pub headers: Option<HeaderMap>,
    pub reply: NodeReply,
}

/// The longest protocol line `nats-server` takes (its default `max_control_line`, which Orbit's brokers keep). It closes
/// the connection a longer one arrives on, and the Hub's is shared.
const MAX_CONTROL_LINE: usize = 4096;

fn direct_get_subject(stream: &str) -> String {
    format!("$JS.API.DIRECT.GET.{stream}")
}

/// A single response to the validated reply subject. Only this module can choose its destination, except for a direct get
/// ([`NodeReply::direct_get_to`]).
pub struct NodeReply {
    client: Client,
    inbox: Subject,
}

impl NodeReply {
    pub async fn bytes(self, payload: Bytes) -> anyhow::Result<()> {
        Ok(self.client.publish(self.inbox, payload).await?)
    }

    pub fn inbox(&self) -> &str {
        &self.inbox
    }

    /// Whether the line that publishes a direct get on `stream` for `target` stays within [`MAX_CONTROL_LINE`], whatever
    /// the size of its payload.
    pub fn direct_get_fits(target: &str, stream: &str) -> bool {
        let subject = direct_get_subject(stream);
        format!("PUB {subject} {target} {}\r\n", u64::MAX).len() <= MAX_CONTROL_LINE
    }

    /// Has `nats-server` itself send `target` the stored messages of `stream` that the direct get `request` names. The
    /// caller must have checked that the node may read them, that `target` is in its own inbox ([`subject::own_inbox`])
    /// and that the request fits ([`Self::direct_get_fits`]).
    pub async fn direct_get_to(
        &self,
        target: &str,
        stream: &str,
        request: &impl serde::Serialize,
    ) -> anyhow::Result<()> {
        Ok(self
            .client
            .publish_with_reply(
                direct_get_subject(stream),
                target.to_owned(),
                serde_json::to_vec(request)?.into(),
            )
            .await?)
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
    /// Subscribes to `pattern`, `<prefix>.agent.*.<endpoint>`.
    ///
    /// # Errors
    /// The pattern is another one, NATS refused it, or nothing answers the endpoint's requests over the message bus
    /// ([`ask::NODE_ENDPOINTS`]): a node must find there what it finds here.
    pub async fn subscribe(client: &Client, pattern: String) -> anyhow::Result<Self> {
        let endpoint = pattern
            .split_once(".agent.*.")
            .filter(|(prefix, _)| orbit_proto::is_subject_token(prefix))
            .map(|(_, endpoint)| endpoint)
            .filter(|endpoint| orbit_proto::is_subject_token(endpoint));
        let Some(endpoint) = endpoint else {
            anyhow::bail!("expected a <prefix>.agent.*.<endpoint> subscription");
        };
        anyhow::ensure!(
            ask::for_endpoint(endpoint).is_some(),
            "nothing on the message bus stands for the node endpoint {endpoint}"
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
        self.serve_until(concurrency, std::future::pending(), handler)
            .await;
    }

    /// [`Self::serve`], which takes no further request once `stop` is ready and returns when every one it took is answered.
    pub async fn serve_until<F, E>(
        &mut self,
        concurrency: usize,
        stop: impl Future<Output = ()>,
        handler: impl Fn(NodeRequest) -> F,
    ) where
        F: Future<Output = Result<(), E>>,
        E: std::fmt::Display,
    {
        let endpoint = self.pattern.clone();
        let endpoint = endpoint.as_str();
        self.requests()
            .take_until(stop)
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

/// Register the full inventory separately from the filtered Conn relay subscription.
pub async fn register_instance_inventory(
    state: &crate::AppState,
    ready: &mut crate::ready::ReadySubscribers,
) -> anyhow::Result<()> {
    let mut requests = NodeRequests::subscribe(
        &state.nats,
        instance_inventory::subject(&state.subject_prefix, "*"),
    )
    .await?;
    ready.listen("Instance inventory", async move {
        requests
            .serve(1, |request| async move {
                let reply = inventory_reply(&request).await?;
                request.reply.json(&reply).await
            })
            .await;
    });
    Ok(())
}

async fn inventory_reply(request: &NodeRequest) -> anyhow::Result<instance_inventory::Reply> {
    let query: instance_inventory::Request = serde_json::from_slice(&request.payload)
        .map_err(|_| anyhow::anyhow!("malformed Instance inventory request"))?;
    complete_inventory(&request.node, query)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))
}

async fn complete_inventory(
    node: &str,
    query: instance_inventory::Request,
) -> crate::db::Result<instance_inventory::Reply> {
    let ids = crate::db::instances::inventory_ids(node).await?;
    Ok(query.complete(node, ids))
}

/// Answers the full inventory over the message bus from now on.
pub fn answer_instance_inventory(state: &crate::AppState) {
    let answer = async |node: String, payload: Bytes| {
        let query = crate::asks::read(&payload)?;
        Ok::<_, crate::asks::Failure>(complete_inventory(&node, query).await?)
    };
    state.asks.on(ask::INSTANCES, answer);
}

/// Answers the nodes that ask whether their changed firewall still lets them reach the Hub.
pub async fn register_firewall_confirmation(
    state: &crate::AppState,
    ready: &mut crate::ready::ReadySubscribers,
) -> anyhow::Result<()> {
    let mut requests =
        NodeRequests::subscribe(&state.nats, confirm::subject(&state.subject_prefix, "*")).await?;
    ready.listen("firewall confirmation", async move {
        // A node puts its former table back when it waits too long, so one slow read holds up no other node.
        requests
            .serve(16, |request| async move {
                let reply = confirmation(&request).await?;
                request.reply.json(&reply).await
            })
            .await;
    });
    Ok(())
}

async fn confirmation(request: &NodeRequest) -> anyhow::Result<confirm::Reply> {
    let asked: confirm::Request = serde_json::from_slice(&request.payload)
        .map_err(|_| anyhow::anyhow!("malformed firewall confirmation request"))?;
    let confirmed = confirm_issued(&request.node, asked)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    confirmed.ok_or_else(|| {
        anyhow::anyhow!(
            "node {} holds firewall revision {}, which this Hub never gave out to it",
            request.node,
            asked.applied.revision
        )
    })
}

/// The answer to `asked`; none when the Hub never gave that snapshot out to `node`.
async fn confirm_issued(
    node: &str,
    asked: confirm::Request,
) -> crate::db::Result<Option<confirm::Reply>> {
    let issued = crate::db::firewall::issued(node, asked.applied).await?;
    Ok(issued.then(|| asked.confirm(node)))
}

/// Confirms the nodes' firewalls over the message bus from now on.
pub fn answer_firewall_confirmation(state: &crate::AppState) {
    let answer = async |node: String, payload: Bytes| {
        let asked: confirm::Request = crate::asks::read(&payload)?;
        let confirmed = confirm_issued(&node, asked).await?;
        confirmed.ok_or_else(|| {
            let why = "the Hub never gave this firewall snapshot out to the node";
            crate::asks::Failure::from(crate::asks::Refusal::new(crate::asks::DENIED, why))
        })
    };
    state.asks.on(ask::FIREWALL_CONFIRM, answer);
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

/// A request that skipped the inbox check of [`NodeRequests`].
#[cfg(test)]
pub(crate) fn unchecked(client: &Client, node: &str, reply: &str, payload: Vec<u8>) -> NodeRequest {
    NodeRequest {
        node: node.to_owned(),
        payload: payload.into(),
        headers: None,
        reply: NodeReply {
            client: client.clone(),
            inbox: reply.to_owned().into(),
        },
    }
}

/// Whether `reply` is a concrete `_R_.<tokens>` subject, with which `nats-server` replaces the reply inbox of a request
/// it takes from another account. It hands the answer to that request's own inbox and nowhere else.
fn service_reply(reply: &str) -> bool {
    reply
        .strip_prefix("_R_.")
        .is_some_and(|tokens| tokens.split('.').all(orbit_proto::is_subject_token))
}

fn checked(client: &Client, pattern: &str, msg: Message) -> Option<NodeRequest> {
    let (prefix, suffix) = pattern.split_once('*')?;
    let node = msg.subject.strip_prefix(prefix)?.strip_suffix(suffix)?;
    let Some(inbox) = msg
        .reply
        .filter(|reply| subject::own_inbox(node, reply) || service_reply(reply))
    else {
        tracing::warn!(
            node,
            endpoint = pattern,
            "dropping node request without an owned reply inbox or a service reply"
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

    #[laravel::test(app = crate::testing::testing)]
    async fn instance_inventory_binds_subject_and_reads_all_states(app: laravel::Application) {
        use crate::db::{self, instances};
        use chrono::Utc;
        use std::collections::HashSet;

        let state = crate::testing::state(&app).await;
        let mut expected = HashSet::new();
        for (slug, status, power) in [
            ("creating", "creating", "awake"),
            ("awake", "active", "awake"),
            ("parked", "active", "asleep"),
            // Any additional in-flight states must stay visible without an allowlist.
            ("provisioning", "provisioning", "asleep"),
            ("waking", "active", "waking"),
            ("failed", "failed", "asleep"),
            ("destroying", "destroying", "awake"),
        ] {
            let id = crate::testing::instance(slug).await;
            instances::set_status(id, status, Utc::now()).await.unwrap();
            instances::set_power(id, power, Utc::now()).await.unwrap();
            expected.insert(id.unsigned_abs());
        }
        db::insert_node("other", "host2", &[], Utc::now())
            .await
            .unwrap();
        db::set_nats_key("n1", "fixture-one").await.unwrap();
        db::set_nats_key("other", "fixture-two").await.unwrap();
        let query = instance_inventory::Request::fresh();
        let mut body = serde_json::to_value(&query).unwrap();
        // A payload cannot choose the Node, and the reply must go to its own inbox.
        body["node"] = "other".into();
        let message = |node: &str, inbox: &str| {
            test_message(
                instance_inventory::subject("alt", node),
                Some(inbox),
                serde_json::to_vec(&body).unwrap(),
            )
        };
        let mut requests = NodeRequests::fixture(
            &state.nats,
            instance_inventory::subject("alt", "*"),
            [
                message("other", "_INBOX.n1.abc"),
                message("n1", "_INBOX.other.abc"),
                message("n1", "_INBOX.n1.abc"),
                message("other", "_INBOX.other.abc"),
            ],
        );
        let local = requests.next().await.unwrap();
        let remote = requests.next().await.unwrap();
        assert!(requests.next().await.is_none());
        let read = async |request: &NodeRequest| {
            let reply = inventory_reply(request).await.unwrap();
            query
                .validate(&request.node, &serde_json::to_vec(&reply).unwrap())
                .unwrap()
        };
        assert_eq!(read(&local).await, expected);
        assert!(read(&remote).await.is_empty());
        let foreign = crate::testing::instance("foreign").await;
        db::sql(
            "UPDATE instances SET node = (SELECT id FROM nodes WHERE name = 'other') WHERE id = ?1",
        )
        .unwrap()
        .bind(foreign)
        .update()
        .await
        .unwrap();
        assert_eq!(read(&local).await, expected);
        assert_eq!(read(&remote).await, HashSet::from([foreign.unsigned_abs()]));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn instance_inventory_over_the_bus_is_the_nodes_own(app: laravel::Application) {
        let state = crate::testing::state(&app).await;
        answer_instance_inventory(&state);
        crate::managed::answer_nodes(&state);
        let own = crate::testing::instance("own").await.unsigned_abs();
        crate::db::insert_node("other", "host2", &[], chrono::Utc::now())
            .await
            .unwrap();
        for node in ["n1", "other"] {
            crate::db::set_nats_key(node, node).await.unwrap();
        }
        let query = instance_inventory::Request::fresh();
        let payload = serde_json::to_vec(&query).unwrap();
        for (node, expected) in [("n1", vec![own]), ("other", vec![])] {
            let asked = state.asks.test_ask(ask::INSTANCES, node, payload.clone());
            let ids = query.validate(node, &asked.await.unwrap()).unwrap();
            assert_eq!(ids, expected.into_iter().collect());
            let managed = state.asks.test_ask(ask::MANAGED, node, "").await.unwrap();
            assert_eq!(managed, r#"{"tools":[],"processes":[]}"#);
        }
        for (what, node, payload, code) in [
            (
                ask::INSTANCES,
                "n1",
                "synthetic-secret",
                crate::asks::INVALID,
            ),
            (ask::INSTANCES, "nobody", "{}", crate::asks::UNKNOWN_NODE),
            (ask::MANAGED, "nobody", "", crate::asks::UNKNOWN_NODE),
        ] {
            let refused = state.asks.test_ask(what, node, payload).await;
            let refused = refused.unwrap_err();
            assert_eq!(refused.code, code, "{what}");
            assert!(!refused.message.contains("synthetic-secret"));
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn instance_inventory_never_answers_a_failed_read(app: laravel::Application) {
        let state = crate::testing::state(&app).await;
        let mut requests = NodeRequests::fixture(
            &state.nats,
            instance_inventory::subject("alt", "*"),
            [test_message(
                instance_inventory::subject("alt", "mac"),
                Some("_INBOX.mac.abc"),
                serde_json::to_vec(&instance_inventory::Request::fresh()).unwrap(),
            )],
        );
        let mut request = requests.next().await.unwrap();
        assert!(inventory_reply(&request).await.is_err());
        crate::db::insert_node("mac", "host", &[], chrono::Utc::now())
            .await
            .unwrap();
        assert!(inventory_reply(&request).await.is_err(), "unenrolled Node");
        crate::db::set_nats_key("mac", "fixture").await.unwrap();
        assert!(inventory_reply(&request).await.is_ok());
        crate::db::sql("ALTER TABLE instances RENAME TO unavailable")
            .unwrap()
            .statement()
            .await
            .unwrap();
        assert!(inventory_reply(&request).await.is_err());
        request.payload = Bytes::from_static(b"synthetic-secret");
        assert!(
            !inventory_reply(&request)
                .await
                .unwrap_err()
                .to_string()
                .contains("synthetic-secret")
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_firewall_is_confirmed_only_for_a_revision_issued_to_that_node(
        app: laravel::Application,
    ) {
        use orbit_proto::firewall::{Snapshot, TransportPorts};
        use std::num::NonZeroU16;

        let state = crate::testing::state(&app).await;
        for node in ["a", "b"] {
            crate::db::insert_node(node, "host", &[], chrono::Utc::now())
                .await
                .unwrap();
            crate::db::set_nats_key(node, &format!("fixture-{node}"))
                .await
                .unwrap();
        }
        let applied = |revision, port| {
            let ports = TransportPorts::bootstrap(NonZeroU16::new(port).unwrap());
            Snapshot::new(revision, Vec::new(), ports, Vec::new()).applied()
        };
        for (revision, port) in [(1, 4251), (2, 4252)] {
            crate::db::firewall::number("a", applied(revision, port), Default::default(), None)
                .await
                .unwrap();
        }
        answer_firewall_confirmation(&state);
        // Over both transports alike. The bus says why it has no answer.
        let over_bus = async |node: &str, asked: confirm::Request| {
            let payload = serde_json::to_vec(&asked).unwrap();
            let answer = state.asks.test_ask(ask::FIREWALL_CONFIRM, node, payload);
            let answer = answer.await.map_err(|refusal| refusal.code)?;
            Ok::<_, String>(asked.confirmed_by(node, &answer))
        };
        let answer = async |node: &str, applied| {
            let asked = confirm::Request::fresh(applied);
            let bus = over_bus(node, asked).await;
            let message = test_message(
                confirm::subject("alt", node),
                Some(&format!("_INBOX.{node}.abc")),
                serde_json::to_vec(&asked).unwrap(),
            );
            let mut requests =
                NodeRequests::fixture(&state.nats, confirm::subject("alt", "*"), [message]);
            let request = requests.next().await.unwrap();
            let reply = confirmation(&request).await.ok();
            let confirmed =
                reply.map(|reply| asked.confirmed_by(node, &serde_json::to_vec(&reply).unwrap()));
            assert_eq!(bus.as_ref().ok().copied(), confirmed, "{bus:?}");
            confirmed
        };
        // The one it holds after it put a newer one back counts as well.
        assert_eq!(answer("a", applied(2, 4252)).await, Some(true));
        assert_eq!(answer("a", applied(1, 4251)).await, Some(true));
        // Another node's, one never given out, and a number with other content get no answer.
        assert_eq!(answer("b", applied(2, 4252)).await, None);
        assert_eq!(answer("a", applied(3, 4252)).await, None);
        assert_eq!(answer("a", applied(2, 4251)).await, None);
        assert_eq!(answer("a", applied(u64::MAX, 4252)).await, None);
        let foreign = over_bus("b", confirm::Request::fresh(applied(2, 4252))).await;
        assert_eq!(foreign, Err(crate::asks::DENIED.to_owned()));
        let malformed = state
            .asks
            .test_ask(ask::FIREWALL_CONFIRM, "a", "synthetic-secret");
        assert_eq!(malformed.await.unwrap_err().code, crate::asks::INVALID);
        // A Hub rolled back to an earlier release numbers a snapshot without this table. It counts all the same, also
        // once the next one replaced it.
        let digest = applied(3, 4253).digest.to_string();
        crate::db::sql(
            "UPDATE nodes SET firewall_revision = 3, firewall_digest = ?1 WHERE name = 'a'",
        )
        .unwrap()
        .bind(digest)
        .update()
        .await
        .unwrap();
        assert_eq!(answer("a", applied(3, 4253)).await, Some(true));
        crate::db::firewall::number("a", applied(4, 4254), Default::default(), None)
            .await
            .unwrap();
        assert_eq!(answer("a", applied(3, 4253)).await, Some(true));
        // A node this far behind has to take a newer one first.
        crate::db::firewall::number("a", applied(150, 4255), Default::default(), None)
            .await
            .unwrap();
        assert_eq!(answer("a", applied(4, 4254)).await, None);
        assert_eq!(answer("a", applied(150, 4255)).await, Some(true));
        // Nor does a node that is no longer enrolled.
        crate::db::sql("UPDATE nodes SET nats_key = NULL WHERE name = 'a'")
            .unwrap()
            .update()
            .await
            .unwrap();
        assert_eq!(answer("a", applied(150, 4255)).await, None);
    }

    fn invalid_requests() -> Vec<Message> {
        let topic = subject::power("orbit", "node");
        let mut messages: Vec<_> = [
            None,
            Some("$JS.API.STREAM.DELETE.ORBIT_ORDERS"),
            Some("$KV.orbit_presence.victim"),
            Some("_INBOX.other.abc"),
            Some("_INBOX.node.*"),
            Some("_R_"),
            Some("_R_."),
            Some("_R_.*"),
            Some("_R_.>"),
            Some("_R_.x.>"),
            Some("_R_..x"),
            Some("_R_.x."),
            Some("_R_.x y"),
            Some("_R_x.y"),
            Some("other._R_.x"),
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
        for pattern in [
            "*.agent.node.power",
            "orbit.agent.*.*",
            "orbit.agent.*.>",
            // Nothing stands for it on the message bus.
            "orbit.agent.*.orders",
        ] {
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
    async fn owned_inboxes_and_service_replies_are_admitted() {
        let state = crate::AppState::offline().await;
        let replies = ["_INBOX.node.abc", "_R_.yVQJgk", "_R_.yVQJgk.fP2en0"];
        let messages =
            replies.map(|reply| test_message(subject::power("orbit", "node"), Some(reply), vec![]));
        let mut requests =
            NodeRequests::fixture(&state.nats, subject::power_all("orbit"), messages);
        for reply in replies {
            let request = requests.next().await.unwrap();
            assert_eq!(request.node, "node");
            assert_eq!(request.reply.inbox(), reply);
        }
        assert!(requests.next().await.is_none());
    }

    /// Through a real `nats-server`: a node in its own account calls the Hub in `ORBIT` through a service import, and
    /// the Hub's answer reaches the node's inbox.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_request_from_another_account_is_answered() {
        let server = crate::bus::test_nats::Nats::start_with(
            r#"accounts {
              ORBIT { users: [ { user: hub, password: hub } ], exports: [ { service: "orbit.agent.*.power" } ] }
              NODE_a {
                users: [ { user: a, password: a } ]
                imports: [ { service: { account: ORBIT, subject: "orbit.agent.a.power" } } ]
              }
            }"#,
        )
        .await;
        let hub = server.connect_as("hub").await;
        let mut requests = NodeRequests::subscribe(&hub, subject::power_all("orbit"))
            .await
            .unwrap();
        hub.flush().await.unwrap();
        let node = server.connect_as("a").await;
        let answer = async {
            let request = requests.next().await.unwrap();
            assert_eq!(request.node, "a");
            assert!(service_reply(request.reply.inbox()));
            request.reply.bytes("pong".into()).await.unwrap();
        };
        let (reply, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                node.request(subject::power("orbit", "a"), "ping".into()),
                answer
            )
        })
        .await
        .unwrap();
        assert_eq!(reply.unwrap().payload.as_ref(), b"pong");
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
