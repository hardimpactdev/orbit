//! How a node's agent moves from its name to its identity on NATS, and the way from a node's name to its token there
//! ([`crate::db::node_wire`]).
//!
//! The Hub's own code names a node by its current name. The name becomes the token where something leaves for the node, and
//! the token becomes the name where something of the node arrives. Nothing else decides who a node is on the wire.
//!
//! The move of an agent from before the identities:
//!
//! 1. It asks for its identity ([`serve`]). The Hub answers only while nothing of the node is under way, and sends no new
//!    order to the name from then on.
//! 2. It stores the identity and connects as that. The auth callout ([`crate::nats_auth`]) then has [`cut_over`] take away
//!    what the name had, and admits the identity only once nothing is left of it.
//!
//! The records say each step before it is done. An agent that stopped before it stored its identity comes back under its
//! name, which takes the first step back. One that connects as its identity again after a failure, or after a restart of the
//! Hub, finishes the second.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context as _;
use orbit_proto::ActionResult;
use orbit_proto::identity::{self, Identity, Reply, Request};
use tokio::time::Instant;

use crate::db::node_wire::{self as records, Wire};
use crate::node_id::NodeId;
use crate::node_requests::{NodeRequest, NodeRequests};
use crate::operations::{JobError, db_err};
use crate::{AppState, db, nats_auth};

/// How long a new order waits for a node whose agent moves. It is back within seconds.
const MOVE: Duration = Duration::from_secs(if cfg!(any(test, feature = "test-fixtures")) {
    2
} else {
    60
});
/// How often it looks.
const LOOK: Duration = Duration::from_millis(100);
/// How long [`cut_over`] may take. The broker gives the callout less, and the agent then connects again.
const CUTOVER: Duration = Duration::from_secs(30);

/// The refusal of what a node cannot get while its agent moves.
pub const MOVING: &str = "node.identity_moving";

fn moving(node: &str) -> JobError {
    JobError::coded(
        MOVING,
        format_args!(
            "the agent of node {node} is moving to the node's identity; try again shortly"
        ),
    )
}

/// What the Hub holds in memory of the nodes' ways.
#[derive(Debug, Default)]
pub struct Wires {
    /// One admission or removal of a node's connections at a time.
    admissions: Mutex<HashMap<NodeId, Arc<tokio::sync::Mutex<()>>>>,
    /// How many times each node is held: by its orders on their way over NATS or waiting for their receipt, and by who waits for an
    /// object that it writes.
    holds: Mutex<HashMap<NodeId, usize>>,
}

/// A node that keeps its token: an order is on its way there over NATS, or it answers one with an object under its token. The node's
/// agent does not get its identity while one is held.
#[derive(Debug)]
pub struct Held {
    wires: Arc<Wires>,
    node: NodeId,
    /// Who the node is on NATS.
    pub token: String,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.wires.close(self.node);
    }
}

impl Wires {
    /// Waits until nobody else admits or ends connections of `node`, and keeps it so.
    pub async fn admission(&self, node: NodeId) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut admissions = self
                .admissions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Those of nodes that are gone, or that nobody waits for.
            admissions.retain(|_, lock| Arc::strong_count(lock) > 1);
            Arc::clone(admissions.entry(node).or_default())
        };
        lock.lock_owned().await
    }

    fn close(&self, node: NodeId) {
        let mut holds = self.holds.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = holds.get_mut(&node) {
            *count -= 1;
            if *count == 0 {
                holds.remove(&node);
            }
        }
    }

    fn is_held(&self, node: NodeId) -> bool {
        self.holds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&node)
    }

    /// Counts an order of `node` before the records are read, so of an order and a move that begin at once, one sees the
    /// other: the move writes the records first and then looks for orders ([`offer`]).
    fn open(self: &Arc<Self>, node: NodeId) -> Held {
        *self
            .holds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(node)
            .or_default() += 1;
        Held {
            wires: Arc::clone(self),
            node,
            token: String::new(),
        }
    }
}

async fn of(node: &str) -> Result<Wire, JobError> {
    records::of(node)
        .await
        .map_err(db_err)?
        .ok_or_else(|| JobError::coded("node.not_found", format_args!("node {node} not found")))
}

/// Who `node` is on NATS now.
///
/// # Errors
/// `node.not_found`, [`MOVING`] while it is nobody there, or the records cannot be read.
pub async fn token(node: &str) -> Result<String, JobError> {
    of(node).await?.token().ok_or_else(|| moving(node))
}

/// The identity of `node`, under which the Hub keeps what is stored for it or taken from it, whoever the node is on the wire. So no move
/// takes any of it away.
///
/// # Errors
/// `node.not_found`, or the records cannot be read.
pub async fn identity(node: &str) -> Result<String, JobError> {
    Ok(of(node).await?.id.to_string())
}

/// The bucket from which `node` reads what the Hub sends it. Only the Hub names it: a node asks for an object of its own by the
/// object's name, over either transport ([`crate::objects`]).
///
/// # Errors
/// As [`identity`].
pub async fn in_bucket(state: &AppState, node: &str) -> Result<String, JobError> {
    let id = identity(node).await?;
    Ok(orbit_proto::object::in_bucket(&state.subject_prefix, &id))
}

/// The bucket into which `node` writes what it sends the Hub.
///
/// # Errors
/// As [`token`].
pub async fn out_bucket(state: &AppState, node: &str) -> Result<String, JobError> {
    let token = token(node).await?;
    Ok(orbit_proto::object::out_bucket(
        &state.subject_prefix,
        &token,
    ))
}

/// `result`, which `node` answered to an order over a transport where it is `wire`, as the Hub reads it: the state of the node that
/// comes with it says the node's name. One of anybody else is taken out.
pub(crate) fn own_state(node: &str, wire: &str, result: &mut ActionResult) {
    let Some(output) = result.output.as_object_mut() else {
        return;
    };
    let Some(about) = output
        .get_mut("state")
        .and_then(|state| state.get_mut("node"))
    else {
        return;
    };
    if about == wire {
        *about = node.into();
    } else {
        tracing::warn!(%node, "an answer came with another node's state");
        output.remove("state");
    }
}

/// Holds `node` to who it is on NATS: for a new order until that ended, and until the Hub took the object that the node answers with.
/// While the agent moves this waits for that, for a while.
///
/// # Errors
/// As [`token`]. [`MOVING`] when the agent did not come back in time.
pub async fn hold(state: &AppState, node: &str) -> Result<Held, JobError> {
    let give_up = Instant::now() + MOVE;
    let id = of(node).await?.id;
    loop {
        let mut order = state.wires.open(id);
        if let Some(token) = of(node).await?.for_orders() {
            order.token = token;
            return Ok(order);
        }
        drop(order);
        if Instant::now() >= give_up {
            return Err(moving(node));
        }
        tokio::time::sleep(LOOK).await;
    }
}

/// Subscribes to the agents that ask for their identity.
///
/// # Errors
/// NATS refused it.
pub async fn start(state: &AppState) -> anyhow::Result<NodeRequests> {
    let pattern = identity::subject(&state.subject_prefix, "*");
    let requests = NodeRequests::subscribe(&state.nats, pattern).await?;
    state.nats.flush().await?;
    Ok(requests)
}

/// Answers them until the subscription ends.
pub async fn serve(state: AppState, mut requests: NodeRequests) {
    requests.serve(16, |request| answer(&state, request)).await;
}

async fn answer(state: &AppState, request: NodeRequest) -> anyhow::Result<()> {
    let refused = |code: &str, message: &str| Reply::Refused {
        code: code.into(),
        message: message.into(),
    };
    let Ok(asked) = serde_json::from_slice::<Request>(&request.payload) else {
        let reply = refused(identity::REFUSED, "the request is malformed");
        return request.reply.json(&reply).await;
    };
    let offered = offer(state, &request.node, &request.wire, &asked).await;
    let reply = match &offered {
        Ok(Offer::Identity(identity, _held)) => Reply::Identity(identity.clone()),
        Ok(Offer::Busy) => refused(identity::BUSY, "the node has work under way; ask again"),
        Ok(Offer::Refused) => refused(
            identity::REFUSED,
            "the node does not have this name on NATS any more",
        ),
        Err(error) => {
            tracing::warn!(node = %request.node, %error, "cannot give a node its identity");
            refused(identity::UNAVAILABLE, "the Hub could not answer; ask again")
        }
    };
    // Before the claim on the node ends.
    request.reply.json(&reply).await
}

enum Offer {
    /// The answer, with the node held until it is sent.
    Identity(Identity, crate::locks::Claim),
    Busy,
    Refused,
}

/// Gives the agent that is `token` on NATS the identity of its node `node`, if nothing of the node is under way, and stops
/// new orders to its name first. Asking again changes nothing, also after a restart of the Hub.
async fn offer(
    state: &AppState,
    node: &str,
    token: &str,
    request: &Request,
) -> anyhow::Result<Offer> {
    let read = |error: laravel::Error| anyhow::anyhow!("{error}");
    let Some(wire) = records::of(node).await.map_err(read)? else {
        return Ok(Offer::Refused);
    };
    if wire.legacy.as_deref() != Some(token) || wire.token().as_deref() != Some(token) {
        return Ok(Offer::Refused);
    }
    let Some(nats_key) = db::get_node(node)
        .await
        .map_err(read)?
        .and_then(|node| node.nats_key)
    else {
        return Ok(Offer::Refused);
    };
    let Ok(held) = state.locks.try_claim_nodes([wire.id]) else {
        return Ok(Offer::Busy);
    };
    if has_work(state, wire.id, token).await? {
        return Ok(Offer::Busy);
    }
    if !records::begin_migration(wire.id, token)
        .await
        .map_err(read)?
    {
        return Ok(Offer::Refused);
    }
    // An order that began before the records said so.
    match has_work(state, wire.id, token).await {
        Ok(false) => {}
        found => {
            records::abandon_migration(wire.id).await.map_err(read)?;
            return found.map(|_| Offer::Busy);
        }
    }
    let key = db::hub_key::signing_key().await.map_err(read)?;
    let identity = Identity::sign(&key, request, token, &nats_key, wire.id.to_string());
    tracing::info!(%node, "the node's agent moves to the node's identity");
    Ok(Offer::Identity(identity, held))
}

/// Whether anything that went to the node's name may not be over: an order that somebody sends or waits for, one the agent
/// has not acknowledged, an object of the node's that the Hub has yet to take, a chat it observed that the extensions have not taken,
/// or an Operation that sent an order and may send it again. What is stored for the node does not count: it is under the identity.
async fn has_work(state: &AppState, node: NodeId, token: &str) -> anyhow::Result<bool> {
    if state.wires.is_held(node) {
        return Ok(true);
    }
    let operations = db::order_transports::open_on_nats(node).await;
    if operations.map_err(|error| anyhow::anyhow!("{error}"))? {
        return Ok(true);
    }
    let unfinished = state.bus.unfinished_orders(token).await;
    if unfinished.map_err(anyhow::Error::msg)? != (0, 0) {
        return Ok(true);
    }
    // What the node wrote for the Hub, also before the Hub started.
    let objects = state.bus.holds_objects(token).await;
    if objects.map_err(anyhow::Error::msg)? {
        return Ok(true);
    }
    Ok(!crate::conn_relay::drained(state, token).await?)
}

/// Moves what a Hub from before the identities stored for the nodes under their names to the identities, where this one keeps it. Called
/// before the Hub answers any node and goes on with its Operations. What fails here is tried again when the node's agent moves, and
/// that does not end without it.
pub async fn adopt(state: &AppState) -> crate::db::Result<()> {
    for wire in records::all().await?.into_values() {
        let Some(legacy) = &wire.legacy else { continue };
        let _admission = state.wires.admission(wire.id).await;
        if let Err(error) = adopt_node(state, &wire, legacy).await {
            tracing::error!(node = %wire.name, error = %format!("{error:#}"), "what is stored for a node stays under its name");
        }
    }
    Ok(())
}

async fn adopt_node(state: &AppState, wire: &Wire, legacy: &str) -> anyhow::Result<()> {
    let id = wire.id.to_string();
    let artifacts = state.artifacts.adopt_node(legacy, &id);
    artifacts.context("move the artifacts of the node's former name")?;
    let objects = crate::objects::adopt_in_bucket(state, legacy, &id).await;
    objects.map_err(anyhow::Error::msg)
}

/// Takes away what the node's name `legacy` had on NATS, and makes its identity its token once nothing is left. The caller
/// holds the node's admission ([`Wires::admission`]), so nobody gets in under the name meanwhile.
///
/// # Errors
/// Something may be left. The name stays worth nothing, and the identity too, until a repeat finishes it.
pub(crate) async fn cut_over(state: &AppState, wire: &Wire, legacy: &str) -> anyhow::Result<()> {
    let read = |error: laravel::Error| anyhow::anyhow!("{error}");
    records::begin_cutover(wire.id).await.map_err(read)?;
    // The name opens nothing from here on. The lane finds the identity without anybody telling it.
    state.artifacts.forget_name(legacy);
    let clean = async {
        nats_auth::end_sessions(state, legacy)
            .await
            .context("end the sessions of the node's former name")?;
        // Nobody adds to it any more.
        while !crate::conn_relay::drained(state, legacy).await? {
            tokio::time::sleep(LOOK).await;
        }
        adopt_node(state, wire, legacy).await?;
        state
            .bus
            .forget_node(&state.nats, legacy)
            .await
            .map_err(anyhow::Error::msg)?;
        crate::egress::retire(state, legacy, wire.id)
            .await
            .context("retire the internet policy of the node's former name")
    };
    tokio::time::timeout(CUTOVER, clean)
        .await
        .map_err(|_| anyhow::anyhow!("it took too long"))??;
    anyhow::ensure!(
        records::finish_cutover(wire.id, legacy)
            .await
            .map_err(read)?,
        "the records of the node changed meanwhile"
    );
    tracing::info!(node = %wire.name, id = %wire.id, "the node's agent moved to the node's identity");
    // The node hears of its policy under its identity from now on.
    state.egress_changed.notify_one();
    Ok(())
}

#[cfg(test)]
#[path = "node_wire_tests.rs"]
mod tests;
